// Values exported by the native adapter for common Pi tool declarations.
const optional = Symbol("optional");
const primitive = type => (options={}) => ({type,...options});
export const Type = {
  String:primitive("string"), Number:primitive("number"), Integer:primitive("integer"),
  Boolean:primitive("boolean"), Null:primitive("null"), Any:(options={})=>({...options}),
  Unknown:(options={})=>({...options}),
  Literal:(value,options={})=>({const:value,type:typeof value,...options}),
  Array:(items,options={})=>({type:"array",items,...options}),
  Union:(anyOf,options={})=>({anyOf,...options}),
  Optional:schema=>({...schema,[optional]:true}),
  Object(properties,options={}) {
    const required=Object.keys(properties).filter(key=>!properties[key][optional]);
    return {type:"object",properties,...required.length && {required},...options};
  }
};
export const defineTool = tool => tool;
export const defineExtension = extension => extension;
export const StringEnum = (values,options={})=>({type:"string",enum:values,...options});
